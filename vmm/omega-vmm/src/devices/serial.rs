use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use vm_device::MutDevicePio;
use vm_device::bus::{PioAddress, PioAddressOffset};
use vm_superio::serial::SerialEvents;
use vm_superio::{Serial, Trigger};
use vmm_sys_util::eventfd::EventFd;

const IER: u8 = 1;
const LCR: u8 = 3;
const LCR_8N1: u8 = 0x03;
const MCR: u8 = 4;
const MCR_OUT2: u8 = 0x08;
const SCR: u8 = 7;

/// A 16550A UART, its interrupt an irqfd.
pub(crate) struct SerialDevice(Serial<EventFdTrigger, InputEvents, Box<dyn Write + Send>>);

impl SerialDevice {
    pub(crate) fn new(irqfd: EventFd, out: Box<dyn Write + Send>) -> io::Result<Self> {
        let events = InputEvents(Arc::new(EventFd::new(0)?));
        Ok(Self(Serial::with_events(
            EventFdTrigger(irqfd),
            events,
            out,
        )))
    }

    /// Sets the registers back, as at power on; input waits for the guest.
    pub(crate) fn reset(&mut self) {
        const REGISTERS: [(u8, u8); 4] = [(LCR, LCR_8N1), (IER, 0), (MCR, MCR_OUT2), (SCR, 0)];
        for (register, value) in REGISTERS {
            // Only sending a byte can fail.
            drop(self.0.write(register, value));
        }
    }
}

#[derive(Debug)]
pub(crate) struct EventFdTrigger(EventFd);

impl Trigger for EventFdTrigger {
    type E = io::Error;

    fn trigger(&self) -> io::Result<()> {
        self.0.write(1)
    }
}

/// Signals when the receive FIFO empties.
#[derive(Debug)]
pub(crate) struct InputEvents(Arc<EventFd>);

impl SerialEvents for InputEvents {
    fn buffer_read(&self) {}
    fn out_byte(&self) {}
    fn tx_lost_byte(&self) {}
    fn in_buffer_empty(&self) {
        drop(self.0.write(1));
    }
}

impl MutDevicePio for SerialDevice {
    fn pio_read(&mut self, _base: PioAddress, offset: PioAddressOffset, data: &mut [u8]) {
        if let [byte] = data {
            *byte = self.0.read(offset as u8);
        }
    }

    fn pio_write(&mut self, _base: PioAddress, offset: PioAddressOffset, data: &[u8]) {
        if let &[byte] = data {
            drop(self.0.write(offset as u8, byte));
        }
    }
}

/// Feeds the receive FIFO, waiting while it is full.
pub(crate) struct SerialInput(pub Arc<Mutex<SerialDevice>>);

impl Write for SerialInput {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            let emptied = {
                let serial = &mut self.0.lock().unwrap().0;
                let room = serial.fifo_capacity().min(buf.len());
                if room > 0 || buf.is_empty() {
                    return serial
                        .enqueue_raw_bytes(&buf[..room])
                        .map_err(|e| io::Error::other(format!("{e:?}")));
                }
                Arc::clone(&serial.events().0)
            };
            emptied.read()?;
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
