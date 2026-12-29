//! `e2e-agent`: does in a guest what a test on the host asks, until the host
//! hangs up.

#[cfg(target_os = "linux")]
mod serve;

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    serve::run()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    panic!("a Linux guest runs this: tools/mkinitramfs.sh builds it");
}
