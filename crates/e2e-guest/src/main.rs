//! `e2e-guest TEST`: the end-to-end tests the guest runs.

#[cfg(target_os = "linux")]
mod tests;

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    tests::main()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    panic!("a Linux guest runs this: tools/mkinitramfs.sh builds it");
}
