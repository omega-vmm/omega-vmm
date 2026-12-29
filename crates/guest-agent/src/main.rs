//! `guest-agent`: serves the library's `Agent` on the guest's vsock.

#[cfg(target_os = "linux")]
mod vsock;

#[cfg(target_os = "linux")]
fn main() -> std::io::Result<()> {
    let agent = guest_agent::Agent::default();
    let listener = vsock::listen(guest_agent::PORT)?;
    loop {
        let connection = vsock::accept(&listener)?;
        let agent = agent.clone();
        std::thread::spawn(move || {
            // The client is gone, and with it who to tell.
            drop(agent.serve(connection));
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    panic!("a Linux guest runs this: tools/mkinitramfs.sh builds it");
}
