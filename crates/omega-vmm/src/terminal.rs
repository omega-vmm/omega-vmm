use anyhow::Result;
use machine::StopReason;
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::sync::mpsc::{self, Sender};
use std::thread;
use vmm_sys_util::terminal::Terminal;

/// Feeds stdin to a console until it closes. A terminal is raw while this
/// lives: Ctrl-A x stops the VM, and Ctrl-A Ctrl-A sends Ctrl-A.
#[derive(Debug)]
pub(crate) struct Stdin {
    /// The terminal, by a descriptor of its own: the reader holds stdin's
    /// lock while it waits for a key, and would hold off its restoring.
    tty: Option<Tty>,
}

/// A descriptor of the terminal on stdin.
#[derive(Debug)]
struct Tty(OwnedFd);

// SAFETY: the descriptor is a terminal's, open as long as `Tty` lives.
unsafe impl Terminal for Tty {
    fn tty_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

impl Stdin {
    pub(crate) fn start(
        input: Box<dyn Write + Send>,
        exit: Sender<Result<StopReason>>,
    ) -> io::Result<Self> {
        let tty = io::stdin().is_terminal();
        let terminal = if tty {
            let terminal = Tty(io::stdin().as_fd().try_clone_to_owned()?);
            terminal.set_raw_mode()?;
            Some(terminal)
        } else {
            None
        };
        thread::spawn(move || {
            if tty {
                read_keys(io::stdin(), input, &exit);
            } else {
                drop(io::copy(&mut io::stdin(), &mut { input }));
            }
        });
        Ok(Self { tty: terminal })
    }
}

impl Drop for Stdin {
    fn drop(&mut self) {
        if let Some(tty) = &self.tty {
            _ = tty.set_canon_mode();
        }
    }
}

/// Has `input` take what is typed on `tty`, until that is to stop the VM. A
/// thread of its own writes, for a guest that reads nothing holds it up, and
/// is one that a user may well want to stop.
fn read_keys(
    mut tty: impl Read,
    mut input: Box<dyn Write + Send>,
    exit: &Sender<Result<StopReason>>,
) {
    let (typed, to_write) = mpsc::channel::<Vec<u8>>();
    thread::spawn(move || {
        for data in to_write {
            if input.write_all(&data).is_err() {
                return;
            }
        }
    });
    let mut buf = [0; 256];
    let mut keys = Keys::default();
    loop {
        let n = match tty.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        let (data, stop) = keys.typed(&buf[..n]);
        // Without a console to take it, Ctrl-A x still stops the VM.
        drop(typed.send(data));
        if stop {
            drop(exit.send(Ok(StopReason::Stopped)));
            return;
        }
    }
}

/// What is typed at a terminal, of which one read may have any number of
/// keys: a slow connection brings several at once.
#[derive(Debug, Default)]
struct Keys {
    /// Ctrl-A was the last.
    escape: bool,
}

impl Keys {
    /// What of `keys` is the guest's, and whether they stop the VM.
    fn typed(&mut self, keys: &[u8]) -> (Vec<u8>, bool) {
        const CTRL_A: u8 = 1;
        let mut data = Vec::with_capacity(keys.len() + 1);
        for &key in keys {
            match (std::mem::take(&mut self.escape), key) {
                (true, b'x') => return (data, true),
                (true, CTRL_A) => data.push(CTRL_A),
                (true, key) => data.extend([CTRL_A, key]),
                (false, CTRL_A) => self.escape = true,
                (false, key) => data.push(key),
            }
        }
        (data, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A console whose guest reads nothing, for as long as the sender is.
    struct Stuck(mpsc::Receiver<()>);

    impl Write for Stuck {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            while self.0.recv().is_ok() {}
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn ctrl_a_x_stops_a_vm_that_reads_nothing() {
        let (exit, stopped) = mpsc::channel();
        let (_reads, stuck) = mpsc::channel();
        let typed = [&[b'a'; 1000][..], b"\x01x"].concat();
        read_keys(&*typed, Box::new(Stuck(stuck)), &exit);
        assert_eq!(stopped.try_recv().unwrap().unwrap(), StopReason::Stopped);
    }

    #[test]
    fn ctrl_a_x_stops_the_vm_however_it_is_read() {
        let typed = |reads: &[&[u8]]| {
            let mut keys = Keys::default();
            let mut data = Vec::new();
            for read in reads {
                let (more, stop) = keys.typed(read);
                data.extend(more);
                if stop {
                    return (data, true);
                }
            }
            (data, false)
        };
        assert_eq!(typed(&[b"\x01", b"x"]), (vec![], true));
        assert_eq!(typed(&[b"ls\x01xls"]), (b"ls".to_vec(), true));
        assert_eq!(typed(&[b"x\x01", b"b"]), (b"x\x01b".to_vec(), false));
        // Ctrl-A Ctrl-A is one of them, and escapes nothing.
        assert_eq!(typed(&[b"\x01\x01x"]), (b"\x01x".to_vec(), false));
        assert_eq!(typed(&[b"\x01", b"\x01", b"x"]), (b"\x01x".to_vec(), false));
    }
}
