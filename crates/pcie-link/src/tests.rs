use super::*;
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
