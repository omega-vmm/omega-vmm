use crate::Line;
use event::eventfd::EventFd;
use std::convert::Infallible;
use std::fmt;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use vm_device::bus::{MmioAddress, MmioAddressOffset, PioAddress, PioAddressOffset};
use vm_device::{MutDeviceMmio, MutDevicePio};
use vm_superio::serial::SerialEvents;
use vm_superio::{Serial, Trigger};

const IER: u8 = 1;
const LCR: u8 = 3;
const LCR_8N1: u8 = 0x03;
const MCR: u8 = 4;
const MCR_OUT2: u8 = 0x08;
const SCR: u8 = 7;

/// A 16550A UART.
pub struct SerialDevice(Serial<LineTrigger, InputEvents, Box<dyn Write + Send>>);

impl SerialDevice {
    pub fn new(line: Line, out: Box<dyn Write + Send>) -> io::Result<Self> {
        let events = InputEvents(Arc::new(EventFd::new(0)?));
        Ok(Self(Serial::with_events(LineTrigger(line), events, out)))
    }

    /// Each register is a byte.
    fn read(&mut self, register: u8, data: &mut [u8]) {
        if let [byte] = data {
            *byte = self.0.read(register);
        }
    }

    fn write(&mut self, register: u8, data: &[u8]) {
        if let &[byte] = data {
            drop(self.0.write(register, byte));
        }
    }

    /// Sets the registers back, as at power on; input waits for the guest.
    pub fn reset(&mut self) {
        const REGISTERS: [(u8, u8); 4] = [(LCR, LCR_8N1), (IER, 0), (MCR, MCR_OUT2), (SCR, 0)];
        for (register, value) in REGISTERS {
            // Only sending a byte can fail.
            drop(self.0.write(register, value));
        }
    }
}

impl fmt::Debug for SerialDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SerialDevice").finish_non_exhaustive()
    }
}

impl MutDevicePio for SerialDevice {
    fn pio_read(&mut self, _: PioAddress, offset: PioAddressOffset, data: &mut [u8]) {
        self.read(offset as u8, data);
    }

    fn pio_write(&mut self, _: PioAddress, offset: PioAddressOffset, data: &[u8]) {
        self.write(offset as u8, data);
    }
}

impl MutDeviceMmio for SerialDevice {
    fn mmio_read(&mut self, _: MmioAddress, offset: MmioAddressOffset, data: &mut [u8]) {
        self.read(offset as u8, data);
    }

    fn mmio_write(&mut self, _: MmioAddress, offset: MmioAddressOffset, data: &[u8]) {
        self.write(offset as u8, data);
    }
}

#[derive(Debug)]
struct LineTrigger(Line);

impl Trigger for LineTrigger {
    type E = Infallible;

    fn trigger(&self) -> Result<(), Infallible> {
        self.0.raise();
        Ok(())
    }
}

/// Signals when the receive FIFO empties.
#[derive(Debug)]
struct InputEvents(Arc<EventFd>);

impl SerialEvents for InputEvents {
    fn buffer_read(&self) {}
    fn out_byte(&self) {}
    fn tx_lost_byte(&self) {}
    fn in_buffer_empty(&self) {
        drop(self.0.write(1));
    }
}

/// Feeds the receive FIFO, waiting while it is full.
#[derive(Debug)]
pub struct SerialInput(pub Arc<Mutex<SerialDevice>>);

impl Write for SerialInput {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            let emptied = {
                let serial = &mut self.0.lock().unwrap().0;
                let room = serial.fifo_capacity().min(buf.len());
                if room > 0 || buf.is_empty() {
                    let queued = serial
                        .enqueue_raw_bytes(&buf[..room])
                        .map_err(|e| io::Error::other(format!("{e:?}")))?;
                    // In loopback mode the UART is off the line, and hears
                    // nothing.
                    return Ok(if queued == 0 { room } else { queued });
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_goes_on_after_loopback() {
        const MCR_LOOP: u8 = 0x10;
        const DATA: u8 = 0;
        let line = Line::new(|| {});
        let serial = SerialDevice::new(line, Box::new(io::sink())).unwrap();
        let serial = Arc::new(Mutex::new(serial));
        let mut input = SerialInput(Arc::clone(&serial));
        serial.lock().unwrap().write(MCR, &[MCR_LOOP]);
        input.write_all(b"lost").unwrap();
        serial.lock().unwrap().write(MCR, &[MCR_OUT2]);
        input.write_all(b"k").unwrap();
        let mut byte = [0];
        serial.lock().unwrap().read(DATA, &mut byte);
        assert_eq!(byte, *b"k");
    }
}
