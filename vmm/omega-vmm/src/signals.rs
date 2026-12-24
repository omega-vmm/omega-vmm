use crate::vm::Exit;
use anyhow::Result;
use libc::{SIGINT, SIGTERM, c_int, sigset_t};
use std::io;
use std::sync::mpsc::Sender;
use std::thread;
use vmm_sys_util::signal::{SIGRTMIN, create_sigset};

/// Has SIGTERM and SIGINT stop the VM. Call it before spawning threads,
/// each of which must block the signals too. A second signal kills the
/// VMM, should stopping take too long.
pub(crate) fn stop_vm(exit: Sender<Result<Exit>>) -> io::Result<()> {
    let signals = create_sigset(&[SIGTERM, SIGINT])?;
    mask(libc::SIG_BLOCK, &signals)?;
    thread::Builder::new()
        .name("signals".into())
        .spawn(move || -> ! {
            let mut signal = 0;
            // SAFETY: sigwait reads the set and writes the signal's number.
            unsafe { libc::sigwait(&raw const signals, &raw mut signal) };
            drop(mask(libc::SIG_UNBLOCK, &signals));
            drop(exit.send(Ok(Exit::Stopped)));
            loop {
                thread::park();
            }
        })?;
    Ok(())
}

/// Has the signal that stops a vCPU interrupt `KVM_RUN` and nothing else.
pub(crate) fn interrupt_vcpus() -> io::Result<()> {
    const extern "C" fn ignore(_: c_int) {}
    // SAFETY: the handler does nothing, so it is safe at any point; glibc
    // has system calls that can be restarted do so.
    match unsafe { libc::signal(SIGRTMIN(), ignore as *const () as libc::sighandler_t) } {
        libc::SIG_ERR => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

fn mask(how: c_int, signals: &sigset_t) -> io::Result<()> {
    // SAFETY: pthread_sigmask reads the set, and writes no old one.
    match unsafe { libc::pthread_sigmask(how, signals, std::ptr::null_mut()) } {
        0 => Ok(()),
        e => Err(io::Error::from_raw_os_error(e)),
    }
}
