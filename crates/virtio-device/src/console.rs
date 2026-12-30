//! virtio-console: one port, its receive queue fed by an `Input`, its
//! transmit queue written to an output.

use super::{Handler, Poll, VirtioDevice, Virtqueue, Workers, readable};
use event::epoll::EventSet;
use log::warn;
use seccomp::Thread;
use std::fmt;
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex};
use virtio_bindings::virtio_ids::VIRTIO_ID_CONSOLE;

const QUEUE_SIZES: [u16; 2] = [256; 2];
const RX: u64 = 0;
const TX: u64 = 1;
const INPUT: u64 = 2;
/// The most bytes moved at once, however long the chain.
const CHUNK: u64 = 4096;

type Output = Arc<Mutex<Box<dyn Write + Send>>>;

/// A virtio console of one port.
pub struct Console {
    input: Option<Arc<PipeReader>>,
    out: Output,
}

impl fmt::Debug for Console {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("console")
    }
}

impl Console {
    /// With a pipe, if `input`, that feeds the receive queue.
    pub fn new(out: Box<dyn Write + Send>, input: bool) -> io::Result<(Self, Option<PipeWriter>)> {
        let (reader, writer) = if input {
            let (r, w) = io::pipe()?;
            // SAFETY: F_SETFL on a descriptor we own.
            if unsafe { libc::fcntl(r.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
                return Err(io::Error::last_os_error());
            }
            (Some(Arc::new(r)), Some(w))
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
    fn name(&self) -> String {
        "virtio-console".to_owned()
    }

    fn device_type(&self) -> u32 {
        VIRTIO_ID_CONSOLE
    }

    fn class_code(&self) -> u32 {
        0x07_8000
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &QUEUE_SIZES
    }

    fn activate(
        &mut self,
        _features: u64,
        queues: Vec<Virtqueue>,
        workers: &mut Workers,
    ) -> io::Result<()> {
        let [rx, tx] = <[Virtqueue; 2]>::try_from(queues).expect("two queues");
        let port = Port {
            rx,
            tx,
            input: self.input.clone(),
            out: Arc::clone(&self.out),
            starved: false,
        };
        workers.spawn(Thread::Console, "console".into(), port)
    }
}

struct Port {
    rx: Virtqueue,
    tx: Virtqueue,
    /// None once it has ended.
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
        let mut ended = false;
        self.rx.guard(|vq| {
            while let Some(chain) = vq.pop()? {
                let mut buf = vec![0; chain.writable_len().min(CHUNK) as usize];
                if buf.is_empty() {
                    vq.add_used(chain.head, 0)?;
                    continue;
                }
                let n = match (&*input).read(&mut buf) {
                    Ok(0) => {
                        ended = true;
                        0
                    }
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
        if ended {
            // It would be readable for ever.
            poll.watch(&*input, INPUT, EventSet::empty());
            self.input = None;
        } else if starved != self.starved {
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
            let mut out = out.lock().unwrap();
            let len = chain.readable_len();
            let mut buf = vec![0; len.min(CHUNK) as usize];
            for at in (0..len).step_by(CHUNK as usize) {
                let n = vq.read(&chain, at, &mut buf)?;
                drop(out.write_all(&buf[..n]));
            }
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
                self.rx.take_notifications();
                self.receive(poll);
            }
            TX => self.transmit(),
            _ => self.receive(poll),
        }
    }

    fn idle(&self) -> bool {
        let input = self.input.as_deref().is_some_and(readable);
        !(self.tx.kicked() || input && (self.rx.kicked() || !self.starved))
    }
}
