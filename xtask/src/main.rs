//! `cargo xtask TASK`: what cargo has no command for, such as the guest's
//! images, signing on macOS and the tests that boot guests. A task first
//! does those it needs.

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Command;

const TOP: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
const MACOS: bool = cfg!(target_os = "macos");
const FUZZ_TARGETS: [&str; 4] = ["link", "pci", "virtio", "vtd"];

#[derive(Parser, Debug)]
#[command(name = "cargo xtask", bin_name = "cargo xtask")]
struct Args {
    #[command(subcommand)]
    task: Task,
}

#[derive(Subcommand, Debug)]
enum Task {
    /// Lint, test and e2e.
    Check,
    /// rustfmt and clippy; on macOS, also of what is only for Linux.
    Lint,
    /// Fuzz what a guest or a linked device controls; needs cargo-fuzz.
    Fuzz {
        /// How long to fuzz each target.
        #[arg(long, default_value_t = 60)]
        seconds: u32,
    },
    /// Build omega-vmm and omega-remote, and on macOS sign omega-vmm.
    Vmm,
    /// The guest image build/guest.cpio, with the e2e tests.
    Guest,
    /// Boot guests to test the VMM, with the tests of crates/e2e-harness.
    E2e {
        /// Runs the tests with this in their names. Two sets need more, and
        /// run only by name: nested, guests of guests, and ubuntu, Ubuntu's
        /// cloud image. What follows is as after `cargo test --`.
        #[arg(
            value_name = "FILTER",
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        args: Vec<OsString>,
    },
    /// Measure the VMM's virtio devices, beside another build's: see
    /// `bench --help`.
    #[command(disable_help_flag = true)]
    Bench {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Boot Ubuntu's cloud image from virtio-blk and give its console
    /// (examples/ubuntu.sh).
    Ubuntu,
}

fn main() -> Result<()> {
    match Args::parse().task {
        Task::Check => {
            lint()?;
            cargo(["test"])?;
            e2e(&[])
        }
        Task::Lint => lint(),
        Task::Fuzz { seconds } => fuzz(seconds),
        Task::Vmm => vmm(),
        Task::Guest => guest(),
        Task::E2e { args } => e2e(&args),
        Task::Bench { args } => bench(&args),
        Task::Ubuntu => {
            vmm()?;
            script("tools/fetch.sh", ["ubuntu"])?;
            script("examples/ubuntu.sh", [])
        }
    }
}

fn lint() -> Result<()> {
    cargo(["fmt", "--all", "--check"])?;
    cargo(["fmt", "--manifest-path", "fuzz/Cargo.toml", "--check"])?;
    clippy(None)?;
    if MACOS {
        clippy(Some("aarch64-unknown-linux-musl"))?;
        clippy(Some("x86_64-unknown-linux-musl"))?;
    }
    Ok(())
}

fn clippy(target: Option<&str>) -> Result<()> {
    // The tests that boot guests are no target unless named, and with
    // --all-targets not even then.
    for targets in [&["--all-targets"][..], &["--test", "vm"]] {
        let mut command = at_top("cargo");
        command.arg("clippy").args(targets);
        if let Some(target) = target {
            command.args(["--target", target]);
        }
        run(command.args(["--", "-D", "warnings"]))?;
    }
    Ok(())
}

fn fuzz(seconds: u32) -> Result<()> {
    for target in FUZZ_TARGETS {
        // cargo-fuzz's sanitizer needs unstable flags of the pinned compiler.
        run(at_top("cargo")
            .env("RUSTC_BOOTSTRAP", "1")
            .args(["fuzz", "run", target, "--"])
            .arg(format!("-max_total_time={seconds}"))
            .args(["-max_len=8192", "-timeout=10", "-malloc_limit_mb=600"]))?;
    }
    Ok(())
}

fn vmm() -> Result<()> {
    cargo([
        "build",
        "--release",
        "-p",
        "omega-vmm",
        "-p",
        "omega-remote",
    ])?;
    if MACOS {
        // Only a program with the entitlement may use Hypervisor.framework.
        run(at_top("codesign").args([
            "--sign",
            "-",
            "--force",
            "--entitlements",
            "crates/omega-vmm/omega-vmm.entitlements",
            "target/release/omega-vmm",
        ]))?;
    }
    Ok(())
}

fn guest() -> Result<()> {
    script("tools/fetch.sh", ["vm"])?;
    script("tools/mkinitramfs.sh", ["build/guest.cpio"])
}

fn e2e(args: &[OsString]) -> Result<()> {
    vmm()?;
    guest()?;
    let mut test = at_top("cargo");
    test.args(["test", "-p", "e2e-harness", "--test", "vm", "--"]);
    let args = match args.split_first() {
        Some((name, args)) if name == "nested" => {
            script("tools/mknested.sh", ["build/nested.cpio"])?;
            test.args(["nested::", "--include-ignored"]);
            args
        }
        Some((name, args)) if name == "ubuntu" => {
            script("tools/fetch.sh", ["ubuntu"])?;
            test.args(["ubuntu::", "--include-ignored"]);
            args
        }
        _ => args,
    };
    run(test.args(args))
}

fn bench(args: &[OsString]) -> Result<()> {
    vmm()?;
    guest()?;
    cargo(["build", "--release", "-p", "e2e-bench"])?;
    // In the caller's directory, to which the paths it is given are relative.
    let mut bench = Command::new(Path::new(TOP).join("target/release/e2e-bench"));
    if !MACOS {
        // Its disk is to be in memory.
        bench.env("TMPDIR", "/dev/shm");
    }
    run(bench.args(args))
}

fn cargo<const N: usize>(args: [&str; N]) -> Result<()> {
    run(at_top("cargo").args(args))
}

/// Runs a script of this checkout's, named from its top.
fn script<const N: usize>(path: &str, args: [&str; N]) -> Result<()> {
    run(at_top(Path::new(TOP).join(path)).args(args))
}

fn at_top(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    command.current_dir(TOP);
    command
}

/// Runs `command`, having shown it, which must succeed.
fn run(command: &mut Command) -> Result<()> {
    let args: Vec<_> = command.get_args().map(OsStr::to_string_lossy).collect();
    let program = Path::new(command.get_program());
    let name = program.strip_prefix(TOP).unwrap_or(program);
    let name = name.display().to_string();
    eprintln!("+ {name} {}", args.join(" "));
    let status = command.status().with_context(|| name.clone())?;
    ensure!(status.success(), "{name}: {status}");
    Ok(())
}
