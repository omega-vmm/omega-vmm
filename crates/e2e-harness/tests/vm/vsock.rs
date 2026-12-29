//! virtio-vsock: 1 MiB echoed, whichever side connects. The one that sends
//! ends its half of the stream, which ends the other's.

use anyhow::{Result, ensure};
use e2e_harness::Vm;
use pci_testing::pattern;
use std::io::{self, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::thread;
use std::time::{Duration, Instant};

const PORT: u32 = 1234;

#[test]
fn the_host_echoes_what_the_guest_sends() -> Result<()> {
    let vm = Vm::boot("--cpus 2")?;
    let listener = UnixListener::bind(format!("{}_{PORT}", vm.vsock().display()))?;
    let host = thread::spawn(move || -> io::Result<()> {
        let (stream, _) = listener.accept()?;
        io::copy(&mut Patient::new(&stream)?, &mut &stream)?;
        stream.shutdown(Shutdown::Write)
    });
    // It checks what comes back.
    vm.exec(&format!("e2e-guest vsock-send {PORT}"))?;
    host.join().expect("the echo")?;
    vm.power_off()
}

#[test]
fn the_guest_echoes_what_the_host_sends() -> Result<()> {
    let vm = Vm::boot("--cpus 2")?;
    vm.sh(&format!("e2e-guest vsock-echo {PORT} >/dev/console 2>&1 &"))?;
    let stream = vm.eventually(|| connect(&vm, PORT));
    let data = pattern(11, 1 << 20);
    let mut back = Vec::new();
    thread::scope(|scope| {
        let sending = scope.spawn(|| {
            (&stream).write_all(&data)?;
            stream.shutdown(Shutdown::Write)
        });
        Patient::new(&stream)?.read_to_end(&mut back)?;
        sending.join().expect("the sender")
    })?;
    assert!(back == data, "{} bytes back, or others", back.len());
    vm.power_off()
}

/// Connects to the guest's `port`, which it has to listen to.
fn connect(vm: &Vm, port: u32) -> Result<UnixStream> {
    let stream = UnixStream::connect(vm.vsock())?;
    writeln!(&stream, "CONNECT {port}")?;
    // A byte at a time, for what follows is the guest's.
    let mut reply = Vec::new();
    while !reply.ends_with(b"\n") {
        let mut byte = [0];
        Patient::new(&stream)?.read_exact(&mut byte)?;
        reply.extend(byte);
    }
    let reply = String::from_utf8_lossy(&reply);
    ensure!(reply.starts_with("OK "), "the device replied {reply:?}");
    Ok(stream)
}

/// Reads that wait, but not for ever. On macOS a blocking read can miss the
/// end of a stream, so these look again and again.
struct Patient<'a>(&'a UnixStream);

impl<'a> Patient<'a> {
    fn new(stream: &'a UnixStream) -> io::Result<Self> {
        stream.set_read_timeout(Some(Duration::from_millis(20)))?;
        Ok(Self(stream))
    }
}

impl Read for Patient<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match self.0.read(buf) {
                Err(e)
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
                        && Instant::now() < deadline => {}
                done => return done,
            }
        }
    }
}
