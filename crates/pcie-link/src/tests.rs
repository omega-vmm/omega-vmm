use super::*;
use crate::tlp::{self, Completion, DeviceRequest, Request};
use pci_spec::Bdf;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

fn pair() -> (Stream, Stream) {
    let (a, b) = UnixStream::pair().unwrap();
    (Stream::Unix(a), Stream::Unix(b))
}

#[test]
fn messages_round_trip() {
    let (mut tx, mut rx) = pair();
    let tlp = vec![0x4000_0001, 0x0000_000f, 0xfee0_0000, 0x1234_5678];
    Message::Tlp(tlp.clone()).write(&mut tx).unwrap();
    Message::Reset.write(&mut tx).unwrap();
    drop(tx);
    assert_eq!(Message::read(&mut rx).unwrap(), Some(Message::Tlp(tlp)));
    assert_eq!(Message::read(&mut rx).unwrap(), Some(Message::Reset));
    assert_eq!(Message::read(&mut rx).unwrap(), None);
}

#[test]
fn a_message_is_whole_once_all_of_it_is_there() {
    let mut bytes = Vec::new();
    Message::Tlp(vec![1, 2, 3]).encode(&mut bytes);
    for n in 0..bytes.len() {
        assert!(!Message::is_whole(&bytes[..n]), "{n} bytes");
    }
    assert!(Message::is_whole(&bytes));
    Message::Reset.encode(&mut bytes);
    assert!(Message::is_whole(&bytes));
    assert!(Message::is_whole(&bytes[16..]));
    // It would be longer than any is, which reading it finds.
    assert!(Message::is_whole(&[0, 0xff, 0xff, 0xff]));
}

/// Whenever it comes: many times, each a little later into the read.
#[test]
fn a_shutdown_ends_a_read_at_either_end() {
    for n in 0..20_000_u32 {
        let (mut a, far) = pair();
        // In turn, the reader's own end, as when a port drops, and the
        // far one.
        let end = if n % 2 == 0 {
            a.try_clone().unwrap()
        } else {
            far.try_clone().unwrap()
        };
        let reading = Arc::new(AtomicBool::new(false));
        let (tx, ended) = mpsc::channel();
        let reader = std::thread::spawn({
            let reading = Arc::clone(&reading);
            move || {
                reading.store(true, Ordering::Release);
                let read = a.read(&mut [0; 4]);
                tx.send(read.unwrap()).unwrap();
            }
        });
        while !reading.load(Ordering::Acquire) {
            std::hint::spin_loop();
        }
        (0..n % 1000).for_each(|_| std::hint::spin_loop());
        end.shutdown().unwrap();
        let read = ended.recv_timeout(Duration::from_secs(5));
        assert_eq!(read, Ok(0), "time {n}");
        reader.join().unwrap();
    }
}

#[test]
fn rejects_bad_headers() {
    for header in [[0, 0, 0, 0], [1, 0, 0, 1], [2, 0, 0, 0], [3, 0, 0, 5]] {
        let (mut tx, mut rx) = pair();
        tx.write_all(&header).unwrap();
        tx.write_all(&[0; 28]).unwrap();
        assert!(Message::read(&mut rx).is_err(), "{header:x?}");
    }
}

#[test]
fn parses_addresses() {
    let unix: Addr = "unix:/tmp/a.sock".parse().unwrap();
    assert_eq!(unix, Addr::Unix("/tmp/a.sock".into()));
    let tcp: Addr = "tcp:127.0.0.1:5000".parse().unwrap();
    assert_eq!(tcp.to_string(), "tcp:127.0.0.1:5000");
    for bad in ["/tmp/a.sock", "unix:", "tcp:5000", "udp:h:1"] {
        assert!(bad.parse::<Addr>().is_err(), "{bad}");
    }
}

/// Memory that is not there.
struct Nothing(mpsc::Sender<&'static str>);

impl Upstream for Nothing {
    fn read(&mut self, _: Bdf, _: u64, _: &mut [u8]) -> bool {
        false
    }
    fn write(&mut self, _: Bdf, _: u64, _: &[u8]) {}
    fn is_msi(&self, _: u64) -> bool {
        false
    }
    fn msi(&mut self, _: u64, _: u32) {}
    fn link_down(&mut self) {
        self.0.send("down").unwrap();
    }
}

/// A port, the device's end of its link, and what tells of the link going
/// down.
fn connected(
    name: &str,
    timeout: Duration,
) -> (DownstreamPort, Stream, mpsc::Receiver<&'static str>) {
    let sock = std::env::temp_dir().join(format!("pcie-link-{name}-{}.sock", std::process::id()));
    let addr = Addr::Unix(sock.clone());
    let listener = addr.listen().unwrap();
    let device = std::thread::spawn(move || listener.accept().unwrap());
    let (tx, down) = mpsc::channel();
    let port = DownstreamPort::connect_with(&addr, Duration::ZERO, Nothing(tx), timeout).unwrap();
    std::fs::remove_file(sock).unwrap();
    (port, device.join().unwrap(), down)
}

const WAIT: Duration = Duration::from_secs(5);

/// The requests come in one write, and one of them in two.
#[test]
fn requests_that_come_together_complete_in_order() {
    let (_port, mut device, _down) = connected("together", WAIT);
    let read = |tag| DeviceRequest::Read {
        requester: Bdf::new(1, 0, 0),
        tag,
        addr: 0x1000,
        len: 4,
        translated: false,
    };
    let mut bytes = Vec::new();
    for tag in 0..100 {
        Message::Tlp(read(tag).encode()).encode(&mut bytes);
    }
    let (most, rest) = bytes.split_at(bytes.len() - 5);
    let mut tx = device.try_clone().unwrap();
    let mut completed = |tag| {
        let Some(Message::Tlp(tlp)) = Message::read(&mut device).unwrap() else {
            panic!("no completion");
        };
        assert_eq!(Completion::decode(&tlp).unwrap().tag, tag);
    };
    tx.write_all(most).unwrap();
    (0..99).for_each(&mut completed);
    tx.write_all(rest).unwrap();
    completed(99);
}

#[test]
fn a_device_that_reads_nothing_loses_its_link() {
    let (port, _device, down) = connected("unread", Duration::from_millis(100));
    let write = Request::write(0x1000, &[0; 64]);
    while port.post(&write).is_ok() {}
    assert_eq!(down.recv_timeout(WAIT), Ok("down"));
    assert!(port.is_closed());
}

#[test]
fn closing_a_link_ends_a_send_and_a_request() {
    let (port, _device, down) = connected("close", Duration::from_mins(1));
    let (tx, ended) = mpsc::channel();
    std::thread::scope(|s| {
        s.spawn(|| {
            assert!(port.request(&Request::read(0x1000, 4)).is_err());
            while port.post(&Request::write(0x1000, &[0; 64])).is_ok() {}
            tx.send(()).unwrap();
        });
        let sender = tx.clone();
        s.spawn(|| {
            let tx = sender;
            while port.post(&Request::write(0x1000, &[0; 64])).is_ok() {}
            tx.send(()).unwrap();
        });
        std::thread::sleep(Duration::from_millis(300));
        assert!(ended.try_recv().is_err(), "both wait");
        port.close();
        for _ in 0..2 {
            ended.recv_timeout(WAIT).unwrap();
        }
    });
    drop(port);
    assert!(down.try_recv().is_err(), "the port took it down");
}

#[test]
fn a_reset_ends_requests_and_holds_later_ones() {
    let (port, mut device, _down) = connected("reset", WAIT);
    let read = Request::read(0x1000, 4);
    let next = |device: &mut Stream| Message::read(device).unwrap().unwrap();
    std::thread::scope(|s| {
        let before = s.spawn(|| port.request(&read));
        assert!(matches!(next(&mut device), Message::Tlp(_)));
        port.begin_reset();
        assert!(before.join().unwrap().is_err(), "ended by the reset");
        let after = s.spawn(|| port.request(&read));
        std::thread::sleep(Duration::from_millis(100));
        port.send_reset().unwrap();
        assert_eq!(next(&mut device), Message::Reset, "before any request");
        assert!(port.in_reset());
        assert!(port.forward(vec![0; 3]).is_err());
        Message::Reset.write(&mut device).unwrap();
        port.await_reset().unwrap();
        let Message::Tlp(tlp) = next(&mut device) else {
            panic!("a second reset");
        };
        let (_, requester, tag) = Request::decode(&tlp).unwrap();
        let ep = Bdf::new(1, 0, 0);
        for cpl in tlp::read_completions(ep, requester, tag, 0x1000, &[7; 4], 128) {
            Message::Tlp(cpl).write(&mut device).unwrap();
        }
        let cpl = after.join().unwrap().unwrap();
        assert_eq!(cpl.data, [0x0707_0707]);
    });
}

/// Neither what no request waits for nor more than was asked for is kept.
#[test]
fn a_device_cannot_answer_more_than_it_is_asked() {
    let (port, mut device, _down) = connected("more", WAIT);
    let completion = |requester, tag, data: &[u32]| Completion {
        requester,
        tag,
        byte_count: 8,
        data: data.to_vec(),
        ..Completion::default()
    };
    let send = |device: &mut Stream, cpl: Completion| {
        Message::Tlp(cpl.encode()).write(device).unwrap();
    };
    std::thread::scope(|s| {
        // Not the first tags, which a request may have by the time they come.
        for unasked in [200, 200, 201] {
            send(&mut device, completion(ROOT, unasked, &[9]));
        }
        let read = s.spawn(|| port.request(&Request::read(0x1000, 8)));
        let Some(Message::Tlp(tlp)) = Message::read(&mut device).unwrap() else {
            panic!("no request");
        };
        let (_, requester, tag) = Request::decode(&tlp).unwrap();
        send(&mut device, completion(requester, tag, &[1]));
        send(&mut device, completion(requester, tag, &[7; 2]));
        send(
            &mut device,
            completion(requester, tag.wrapping_add(1), &[7]),
        );
        let last = Completion {
            byte_count: 4,
            ..completion(requester, tag, &[2])
        };
        send(&mut device, last);
        assert_eq!(read.join().unwrap().unwrap().data, [1, 2]);
    });
}
