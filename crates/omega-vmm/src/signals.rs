use anyhow::Result;
use libc::{SIGINT, SIGTERM, c_int, sigset_t};
use machine::StopReason;
use std::io;
use std::mem::MaybeUninit;
use std::sync::mpsc::Sender;
use std::thread;

/// Has SIGTERM and SIGINT stop the VM. Call it before spawning threads,
/// each of which must block the signals too. A second signal kills the
/// VMM, should stopping take too long.
pub(crate) fn stop_vm(exit: Sender<Result<StopReason>>) -> io::Result<()> {
    let signals = sigset(&[SIGTERM, SIGINT])?;
    mask(libc::SIG_BLOCK, &signals)?;
    thread::Builder::new()
        .name("signals".into())
        .spawn(move || -> ! {
            let mut signal = 0;
            // SAFETY: sigwait reads the set and writes the signal's number.
            unsafe { libc::sigwait(&raw const signals, &raw mut signal) };
            drop(mask(libc::SIG_UNBLOCK, &signals));
            drop(exit.send(Ok(StopReason::Stopped)));
            loop {
                thread::park();
            }
        })?;
    Ok(())
}

fn sigset(signals: &[c_int]) -> io::Result<sigset_t> {
    let mut set = MaybeUninit::uninit();
    // SAFETY: sigemptyset writes the set.
    if unsafe { libc::sigemptyset(set.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: sigemptyset initialized it.
    let mut set = unsafe { set.assume_init() };
    for &signal in signals {
        // SAFETY: sigaddset changes the initialized set.
        if unsafe { libc::sigaddset(&raw mut set, signal) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(set)
}

fn mask(how: c_int, signals: &sigset_t) -> io::Result<()> {
    // SAFETY: pthread_sigmask reads the set, and writes no old one.
    match unsafe { libc::pthread_sigmask(how, signals, std::ptr::null_mut()) } {
        0 => Ok(()),
        e => Err(io::Error::from_raw_os_error(e)),
    }
}
