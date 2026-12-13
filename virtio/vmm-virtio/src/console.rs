//! virtio-console: one port, its receive queue fed by an `Input`, its
//! transmit queue written to an output.

use super::{Handler, Poll, VirtioDevice, Vq, Worker, readable};
use log::warn;
use std::fmt;
use std::io::{self, IsTerminal, PipeReader, PipeWriter, Read, Write};
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex};
use virtio_bindings::virtio_ids::VIRTIO_ID_CONSOLE;
use vmm_sys_util::epoll::EventSet;
use vmm_sys_util::terminal::Terminal;

const QUEUE_SIZES: [u16; 2] = [256; 2];
const RX: u64 = 0;
const TX: u64 = 1;
const INPUT: u64 = 2;

type Output = Arc<Mutex<Box<dyn Write + Send>>>;

pub(crate) struct Console {
    input: Option<Arc<PipeReader>>,
    out: Output,
}

impl fmt::Debug for Console {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("console")
    }
}

impl Console {
    /// With an input, if `input`, that feeds the receive queue.
    pub(crate) fn new(
        out: Box<dyn Write + Send>,
        input: bool,
    ) -> io::Result<(Self, Option<Input>)> {
        let (reader, writer) = if input {
            let (r, w) = io::pipe()?;
            // SAFETY: F_SETFL on a descriptor we own.
            if unsafe { libc::fcntl(r.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
                return Err(io::Error::last_os_error());
            }
            (Some(Arc::new(r)), Some(Input(w)))
        } else {
            (None, None)
        };
        let console = Self {
            input: reader,
            out: Arc::new(Mutex::new(out)),
        };
        Ok((console, writer))
    }
}

impl VirtioDevice for Console {
    fn id(&self) -> u32 {
        VIRTIO_ID_CONSOLE
    }

    fn class(&self) -> u32 {
        0x07_8000
    }

    fn queue_sizes(&self) -> &[u16] {
        &QUEUE_SIZES
    }

    fn activate(&mut self, _features: u64, queues: Vec<Vq>) -> io::Result<Vec<Worker>> {
        let [rx, tx] = <[Vq; 2]>::try_from(queues).expect("two queues");
        let port = Port {
            rx,
            tx,
            input: self.input.clone(),
            out: Arc::clone(&self.out),
            starved: false,
        };
        Ok(vec![Worker::spawn("console".into(), port)?])
    }
}

/// Feeds the console's receive queue.
#[derive(Debug)]
pub(crate) struct Input(PipeWriter);

struct Port {
    rx: Vq,
    tx: Vq,
    input: Option<Arc<PipeReader>>,
    out: Output,
    /// Input waits for receive buffers.
    starved: bool,
}

impl Port {
    fn receive(&mut self, poll: &Poll) {
        let Some(input) = self.input.clone() else {
            return;
        };
        let mut starved = false;
        self.rx.guard(|vq| {
            while let Some(chain) = vq.pop()? {
                let mut buf = vec![0; chain.writable_len() as usize];
                let n = match (&*input).read(&mut buf) {
                    Ok(0) => 0,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => 0,
                    Err(e) => {
                        warn!("console input: {e}");
                        0
                    }
                };
                if n == 0 {
                    vq.unpop();
                    break;
                }
                vq.write(&chain, 0, &buf[..n])?;
                vq.add_used(chain.head, n as u32)?;
            }
            starved = readable(&*input) && !vq.notifications(true)?;
            vq.signal()
        });
        if starved != self.starved {
            let events = if starved {
                EventSet::empty()
            } else {
                EventSet::IN
            };
            poll.watch(&*input, INPUT, events);
            self.starved = starved;
        }
    }

    fn transmit(&mut self) {
        let out = &self.out;
        self.tx.drain(|vq, chain| {
            let mut buf = vec![0; chain.readable_len() as usize];
            vq.read(&chain, 0, &mut buf)?;
            let mut out = out.lock().unwrap();
            drop(out.write_all(&buf));
            drop(out.flush());
            vq.add_used(chain.head, 0)
        });
    }
}

impl Handler for Port {
    fn start(&mut self, poll: &Poll) {
        poll.watch(&*self.rx.kick, RX, EventSet::IN);
        poll.watch(&*self.tx.kick, TX, EventSet::IN);
        if let Some(input) = &self.input {
            poll.watch(&**input, INPUT, EventSet::IN);
        }
        self.receive(poll);
        self.transmit();
    }

    fn event(&mut self, token: u64, _events: EventSet, poll: &Poll) {
        match token {
            RX => {
                drop(self.rx.kick.read());
                self.receive(poll);
            }
            TX => self.transmit(),
            _ => self.receive(poll),
        }
    }

    fn idle(&self) -> bool {
        let input = self.input.as_deref().is_some_and(readable);
        !(self.tx.kicked() || input && self.rx.kicked())
    }
}

/// Feeds stdin to the console until it closes. A terminal is raw while
/// this lives: Ctrl-A x quits, and Ctrl-A Ctrl-A sends Ctrl-A.
#[derive(Debug)]
pub(crate) struct Stdin {
    tty: bool,
}

impl Stdin {
    pub(crate) fn start(input: Input) -> io::Result<Self> {
        let tty = io::stdin().is_terminal();
        if tty {
            io::stdin().lock().set_raw_mode()?;
        }
        std::thread::spawn(move || read_stdin(input, tty));
        Ok(Self { tty })
    }
}

impl Drop for Stdin {
    fn drop(&mut self) {
        if self.tty {
            _ = io::stdin().lock().set_canon_mode();
        }
    }
}

#[expect(clippy::exit, reason = "Ctrl-A x quits the VMM")]
fn read_stdin(Input(mut input): Input, tty: bool) {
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
