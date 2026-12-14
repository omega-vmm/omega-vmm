//! What a test tells the host, in `omega_e2e_protocol` lines.

use anyhow::{Result, bail, ensure};
use omega_e2e_protocol::Line;
use std::fmt::Display;
use std::thread::sleep;
use std::time::Duration;

pub(crate) fn ok<T: Display>(what: T) {
    println!("{}", Line::Ok(what));
}

pub(crate) fn expect<G, W>(name: &str, got: &G, want: &W) -> Result<()>
where
    G: PartialEq<W> + Display + ?Sized,
    W: Display + ?Sized,
{
    ensure!(got == want, "{name}: got {got}, want {want}");
    ok(format_args!("{name} = {got}"));
    Ok(())
}

/// Asks the host for step `name`.
pub(crate) fn step(name: &str) {
    println!("{}", Line::Step(name));
}

/// Waits up to 20 s for `done`: hot-plug takes 5.
pub(crate) fn until<F: FnMut() -> bool>(what: &str, mut done: F) -> Result<()> {
    for _ in 0..200 {
        if done() {
            return Ok(());
        }
        sleep(Duration::from_millis(100));
    }
    bail!("timed out waiting for {what}")
}
