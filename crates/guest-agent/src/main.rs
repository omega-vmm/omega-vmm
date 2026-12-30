//! `guest-agent`: serves the library's `Agent` on the guest's vsock.

#[cfg(target_os = "linux")]
mod vsock;

#[cfg(target_os = "linux")]
fn main() -> std::io::Result<()> {
    serve(&vsock::listen(guest_agent::PORT)?)
}

/// The guest may be short of descriptors or threads for a while: the
/// processes, and their output, are to outlive that.
#[cfg(target_os = "linux")]
fn serve(listener: &std::os::fd::OwnedFd) -> ! {
    let agent = guest_agent::Agent::default();
    loop {
        let served = vsock::accept(listener).and_then(|connection| {
            let agent = agent.clone();
            std::thread::Builder::new().spawn(move || {
                // The client is gone, and with it who to tell.
                drop(agent.serve(connection));
            })
        });
        if let Err(e) = served {
            eprintln!("guest-agent: {e}");
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    panic!("a Linux guest runs this: tools/mkinitramfs.sh builds it");
}
