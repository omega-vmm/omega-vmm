use anyhow::Result;
use machine::StopReason;
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::sync::mpsc::Sender;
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
        std::thread::spawn(move || read_stdin(input, tty, &exit));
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

fn read_stdin(mut input: Box<dyn Write + Send>, tty: bool, exit: &Sender<Result<StopReason>>) {
    let mut buf = [0; 256];
    let mut keys = Keys::default();
    loop {
        let n = match io::stdin().read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        if !tty {
            if input.write_all(&buf[..n]).is_err() {
                return;
            }
            continue;
        }
        let (data, stop) = keys.typed(&buf[..n]);
        if input.write_all(&data).is_err() {
            return;
        }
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
