use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use vmm_sys_util::terminal::Terminal;

/// Feeds stdin to a console until it closes. A terminal is raw while this
/// lives: Ctrl-A x quits, and Ctrl-A Ctrl-A sends Ctrl-A.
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
    pub(crate) fn start(input: Box<dyn Write + Send>) -> io::Result<Self> {
        let tty = io::stdin().is_terminal();
        let terminal = if tty {
            let terminal = Tty(io::stdin().as_fd().try_clone_to_owned()?);
            terminal.set_raw_mode()?;
            Some(terminal)
        } else {
            None
        };
        std::thread::spawn(move || read_stdin(input, tty));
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

#[expect(clippy::exit, reason = "Ctrl-A x quits the VMM")]
fn read_stdin(mut input: Box<dyn Write + Send>, tty: bool) {
    const CTRL_A: u8 = 1;
    let mut buf = [0; 256];
    let mut escape = false;
    loop {
        let n = match io::stdin().read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        let mut data = &buf[..n];
        if tty {
            if escape && data[0] == b'x' {
                _ = io::stdin().lock().set_canon_mode();
                std::process::exit(0);
            }
            if escape && input.write_all(&[CTRL_A]).is_err() {
                return;
            }
            escape = data.ends_with(&[CTRL_A]);
            if escape {
                data = &data[..n - 1];
            }
        }
        if input.write_all(data).is_err() {
            return;
        }
    }
}
