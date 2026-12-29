//! Eventfds that raise interrupts, as KVM's irqfds do, by a thread that
//! waits on them.

use anyhow::Result;
use event::epoll::{ControlOperation, Epoll, EpollEvent, EventSet};
use event::eventfd::EventFd;
use log::warn;
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex};
use std::thread;

/// The eventfds, each with its interrupt.
#[derive(Debug)]
pub(super) struct Lines {
    epoll: Epoll,
    lines: Mutex<Vec<(EventFd, u32)>>,
}

impl Lines {
    /// With a thread that calls `raise` with the interrupt of each eventfd
    /// written, for as long as the VMM.
    pub(super) fn new(raise: impl Fn(u32) + Send + 'static) -> Result<Arc<Self>> {
        let lines = Arc::new(Self {
            epoll: Epoll::new()?,
            lines: Mutex::default(),
        });
        let this = Arc::clone(&lines);
        thread::Builder::new()
            .name("interrupts".into())
            .spawn(move || this.watch(&raise))?;
        Ok(lines)
    }

    pub(super) fn add(&self, line: &EventFd, irq: u32) -> Result<()> {
        let line = line.try_clone()?;
        let mut lines = self.lines.lock().unwrap();
        let event = EpollEvent::new(EventSet::IN, lines.len() as u64);
        self.epoll
            .ctl(ControlOperation::Add, line.as_raw_fd(), event)?;
        lines.push((line, irq));
        drop(lines);
        Ok(())
    }

    fn watch(&self, raise: &impl Fn(u32)) {
        let mut events = [EpollEvent::default(); 4];
        loop {
            let n = match self.epoll.wait(-1, &mut events) {
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    warn!("interrupts: {e}");
                    return;
                }
            };
            for event in &events[..n] {
                let lines = self.lines.lock().unwrap();
                let (line, irq) = &lines[event.data() as usize];
                // Of eventfds that do not block.
                let raised = line.read().is_ok().then_some(*irq);
                drop(lines);
                raised.into_iter().for_each(raise);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use event::eventfd::EFD_NONBLOCK;
    use std::sync::mpsc;

    #[test]
    fn each_eventfd_raises_its_interrupt() {
        let (tx, rx) = mpsc::channel();
        let lines = Lines::new(move |irq| tx.send(irq).unwrap()).unwrap();
        let fds = [32, 33].map(|irq| {
            let fd = EventFd::new(EFD_NONBLOCK).unwrap();
            lines.add(&fd, irq).unwrap();
            (fd, irq)
        });
        for _ in 0..1000 {
            for (fd, irq) in &fds {
                fd.write(1).unwrap();
                assert_eq!(rx.recv().unwrap(), *irq);
            }
        }
    }
}
