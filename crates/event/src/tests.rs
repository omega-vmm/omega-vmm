//! What both hosts' eventfds and epoll do alike.

use crate::epoll::{ControlOperation, Epoll, EpollEvent, EventSet};
use crate::eventfd::{EFD_NONBLOCK, EventFd};
use std::io::{self, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const LONG: i32 = 10_000;

fn eventfd() -> EventFd {
    EventFd::new(EFD_NONBLOCK).unwrap()
}

fn add(epoll: &Epoll, fd: &impl AsRawFd, events: EventSet, token: u64) -> io::Result<()> {
    let event = EpollEvent::new(events, token);
    epoll.ctl(ControlOperation::Add, fd.as_raw_fd(), event)
}

fn modify(epoll: &Epoll, fd: &impl AsRawFd, events: EventSet, token: u64) -> io::Result<()> {
    let event = EpollEvent::new(events, token);
    epoll.ctl(ControlOperation::Modify, fd.as_raw_fd(), event)
}

fn delete(epoll: &Epoll, fd: RawFd) -> io::Result<()> {
    epoll.ctl(ControlOperation::Delete, fd, EpollEvent::default())
}

/// The events that happen within `timeout`, by token.
fn wait(epoll: &Epoll, timeout: i32) -> Vec<(u64, EventSet)> {
    let mut events = [EpollEvent::default(); 16];
    let n = epoll.wait(timeout, &mut events).unwrap();
    let mut events: Vec<_> = (events[..n].iter())
        .map(|e| (e.data(), e.event_set()))
        .collect();
    events.sort_by_key(|e| e.0);
    events
}

fn readable(fd: &impl AsRawFd) -> bool {
    let mut p = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll reads and writes the one pollfd given.
    unsafe { libc::poll(&raw mut p, 1, 0) > 0 }
}

#[test]
fn an_eventfd_adds_up_until_read() {
    let e = eventfd();
    assert_eq!(e.read().unwrap_err().kind(), ErrorKind::WouldBlock);
    e.write(2).unwrap();
    e.write(3).unwrap();
    assert_eq!(e.read().unwrap(), 5);
    assert_eq!(e.read().unwrap_err().kind(), ErrorKind::WouldBlock);
}

#[test]
fn an_eventfd_has_input_while_not_zero() {
    let e = eventfd();
    assert!(!readable(&e));
    e.write(0).unwrap();
    assert!(!readable(&e));
    for _ in 0..100_000 {
        e.write(1).unwrap();
        e.write(1).unwrap();
        assert!(readable(&e));
        assert_eq!(e.read().unwrap(), 2);
    }
    assert!(!readable(&e));
}

#[test]
fn an_eventfd_does_not_wrap() {
    let e = eventfd();
    assert_eq!(
        e.write(u64::MAX).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    e.write(u64::MAX - 1).unwrap();
    assert_eq!(e.write(1).unwrap_err().kind(), ErrorKind::WouldBlock);
    assert_eq!(e.read().unwrap(), u64::MAX - 1);
}

#[test]
fn clones_share_the_counter_and_not_the_descriptor() {
    let e = eventfd();
    let c = e.try_clone().unwrap();
    assert_ne!(e.as_raw_fd(), c.as_raw_fd());
    e.write(1).unwrap();
    assert!(readable(&c));
    c.write(1).unwrap();
    assert_eq!(c.read().unwrap(), 2);
    assert!(!readable(&e));
    drop(e);
    c.write(4).unwrap();
    assert_eq!(c.read().unwrap(), 4);
}

#[test]
fn a_blocking_eventfd_waits() {
    let e = EventFd::new(0).unwrap();
    let other = e.try_clone().unwrap();
    let t = thread::spawn(move || {
        assert_eq!(other.read().unwrap(), u64::MAX - 1);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(other.read().unwrap(), u64::MAX - 1);
        other.read().unwrap()
    });
    thread::sleep(Duration::from_millis(50));
    e.write(u64::MAX - 1).unwrap();
    e.write(u64::MAX - 1).unwrap();
    // Waits for the second read.
    e.write(7).unwrap();
    assert_eq!(t.join().unwrap(), 7);
}

#[test]
fn an_eventfd_takes_no_other_flags() {
    assert!(EventFd::new(1 << 30).is_err());
}

#[test]
fn epoll_is_level_triggered_with_64_bit_tokens() {
    let (epoll, e) = (Epoll::new().unwrap(), eventfd());
    add(&epoll, &e, EventSet::IN, u64::MAX).unwrap();
    assert_eq!(wait(&epoll, 0), []);
    e.write(1).unwrap();
    for _ in 0..3 {
        assert_eq!(wait(&epoll, LONG), [(u64::MAX, EventSet::IN)]);
    }
    e.read().unwrap();
    assert_eq!(wait(&epoll, 0), []);
}

#[test]
fn what_was_ready_before_the_watch_is_reported() {
    let (epoll, e) = (Epoll::new().unwrap(), eventfd());
    e.write(1).unwrap();
    add(&epoll, &e, EventSet::IN, 1).unwrap();
    assert_eq!(wait(&epoll, 0), [(1, EventSet::IN)]);
}

#[test]
fn a_descriptor_is_added_once() {
    let (epoll, e) = (Epoll::new().unwrap(), eventfd());
    let kind = |r: io::Result<()>| r.unwrap_err().kind();
    assert_eq!(
        kind(modify(&epoll, &e, EventSet::IN, 1)),
        ErrorKind::NotFound
    );
    assert_eq!(kind(delete(&epoll, e.as_raw_fd())), ErrorKind::NotFound);
    add(&epoll, &e, EventSet::IN, 1).unwrap();
    let again = add(&epoll, &e, EventSet::IN, 2);
    assert_eq!(kind(again), ErrorKind::AlreadyExists);
    e.write(1).unwrap();
    assert_eq!(wait(&epoll, 0), [(1, EventSet::IN)], "as first added");
    modify(&epoll, &e, EventSet::IN, 3).unwrap();
    assert_eq!(wait(&epoll, 0), [(3, EventSet::IN)]);
    delete(&epoll, e.as_raw_fd()).unwrap();
    assert_eq!(wait(&epoll, 0), []);
    assert_eq!(kind(delete(&epoll, e.as_raw_fd())), ErrorKind::NotFound);
    assert!(delete(&epoll, -1).is_err());
    let closed = add(&epoll, &-1, EventSet::IN, 1);
    assert_eq!(closed.unwrap_err().raw_os_error(), Some(libc::EBADF));
}

/// Its number may be another's by then.
#[test]
fn closing_a_descriptor_stops_its_watch() {
    let epoll = Epoll::new().unwrap();
    for token in 0..100 {
        let e = eventfd();
        e.write(1).unwrap();
        add(&epoll, &e, EventSet::IN, token).unwrap();
        assert_eq!(wait(&epoll, 0), [(token, EventSet::IN)]);
    }
    assert_eq!(wait(&epoll, 0), []);
}

#[test]
fn both_directions_of_a_descriptor_are_one_event() {
    let epoll = Epoll::new().unwrap();
    let (a, mut b) = UnixStream::pair().unwrap();
    add(&epoll, &a, EventSet::IN | EventSet::OUT, 5).unwrap();
    assert_eq!(wait(&epoll, LONG), [(5, EventSet::OUT)]);
    b.write_all(b"x").unwrap();
    assert_eq!(wait(&epoll, LONG), [(5, EventSet::IN | EventSet::OUT)]);
    modify(&epoll, &a, EventSet::IN, 6).unwrap();
    assert_eq!(wait(&epoll, LONG), [(6, EventSet::IN)]);
    modify(&epoll, &a, EventSet::OUT, 7).unwrap();
    assert_eq!(wait(&epoll, LONG), [(7, EventSet::OUT)]);
}

#[test]
fn a_full_stream_has_no_output_until_read() {
    let epoll = Epoll::new().unwrap();
    let (mut a, mut b) = UnixStream::pair().unwrap();
    a.set_nonblocking(true).unwrap();
    let mut sent = 0;
    while let Ok(n) = a.write(&[0; 4096]) {
        sent += n;
    }
    add(&epoll, &a, EventSet::OUT, 1).unwrap();
    assert_eq!(wait(&epoll, 0), []);
    b.read_exact(&mut vec![0; sent]).unwrap();
    assert_eq!(wait(&epoll, LONG), [(1, EventSet::OUT)]);
}

/// The other end may still read.
#[test]
fn the_end_of_a_stream_is_input_and_no_hang_up() {
    let epoll = Epoll::new().unwrap();
    let (mut a, b) = UnixStream::pair().unwrap();
    add(&epoll, &a, EventSet::IN | EventSet::OUT, 1).unwrap();
    b.shutdown(Shutdown::Write).unwrap();
    assert_eq!(wait(&epoll, LONG), [(1, EventSet::IN | EventSet::OUT)]);
    assert_eq!(a.read(&mut [0]).unwrap(), 0);
}

#[test]
fn a_closed_stream_hangs_up() {
    let epoll = Epoll::new().unwrap();
    let (a, b) = UnixStream::pair().unwrap();
    add(&epoll, &a, EventSet::IN | EventSet::OUT, 1).unwrap();
    drop(b);
    let events = wait(&epoll, LONG);
    let all = EventSet::IN | EventSet::OUT | EventSet::HANG_UP;
    assert_eq!(events, [(1, all)]);
    modify(&epoll, &a, EventSet::OUT, 1).unwrap();
    assert!(wait(&epoll, LONG)[0].1.contains(EventSet::HANG_UP));
}

#[test]
fn a_datagram_is_input_until_received() {
    let epoll = Epoll::new().unwrap();
    let (a, b) = UnixDatagram::pair().unwrap();
    add(&epoll, &a, EventSet::IN, 1).unwrap();
    b.send(&[1]).unwrap();
    b.send(&[2]).unwrap();
    for _ in 0..2 {
        assert_eq!(wait(&epoll, LONG), [(1, EventSet::IN)]);
        a.recv(&mut [0]).unwrap();
    }
    assert_eq!(wait(&epoll, 0), []);
}

#[test]
fn a_wait_ends_with_its_timeout() {
    let epoll = Epoll::new().unwrap();
    let began = Instant::now();
    assert_eq!(wait(&epoll, 50), []);
    assert!(began.elapsed() >= Duration::from_millis(49));
    assert!(epoll.wait(0, &mut []).is_err());
}

#[test]
fn a_wait_reports_no_more_than_there_is_room_for() {
    let epoll = Epoll::new().unwrap();
    let fds: Vec<_> = (0..100).map(|_| eventfd()).collect();
    for (n, e) in fds.iter().enumerate() {
        e.write(1).unwrap();
        add(&epoll, e, EventSet::IN, n as u64).unwrap();
    }
    // Every descriptor has its turn.
    let mut events = [EpollEvent::default(); 7];
    let mut seen = 0;
    while seen < fds.len() {
        let n = epoll.wait(0, &mut events).unwrap();
        assert!((1..=events.len()).contains(&n));
        for e in &events[..n] {
            seen += 1;
            fds[e.data() as usize].read().unwrap();
        }
    }
    assert_eq!(epoll.wait(0, &mut events).unwrap(), 0);
}

/// A watch that another thread adds while the wait sleeps.
#[test]
fn a_watch_added_wakes_a_wait() {
    let epoll = Arc::new(Epoll::new().unwrap());
    for _ in 0..100 {
        let e = eventfd();
        e.write(1).unwrap();
        let waiting = Arc::clone(&epoll);
        let t = thread::spawn(move || wait(&waiting, LONG));
        add(&epoll, &e, EventSet::IN, 9).unwrap();
        assert_eq!(t.join().unwrap(), [(9, EventSet::IN)]);
    }
}

/// Two threads signal each other in turn: a signal lost stops both.
#[test]
fn no_wake_up_is_lost_in_turn() {
    const TURNS: usize = 100_000;
    let (there, back) = (eventfd(), eventfd());
    let turns = |mine: &EventFd, other: &EventFd| {
        let epoll = Epoll::new().unwrap();
        add(&epoll, mine, EventSet::IN, 0).unwrap();
        for turn in 0..TURNS {
            assert_eq!(wait(&epoll, LONG).len(), 1, "turn {turn}");
            assert_eq!(mine.read().unwrap(), 1);
            other.write(1).unwrap();
        }
    };
    there.write(1).unwrap();
    thread::scope(|s| {
        s.spawn(|| turns(&there, &back));
        s.spawn(|| turns(&back, &there));
    });
}

/// Many threads signal many eventfds as one waits, which then reads as many
/// signals as were sent, and sleeps only when there are none.
#[test]
fn no_wake_up_is_lost_among_many() {
    const THREADS: usize = 8;
    const FDS: usize = 16;
    const WRITES: usize = 50_000;
    let fds: Vec<_> = (0..FDS).map(|_| eventfd()).collect();
    let epoll = Epoll::new().unwrap();
    for (n, e) in fds.iter().enumerate() {
        add(&epoll, e, EventSet::IN, n as u64).unwrap();
    }
    let write = |first: usize| {
        for i in 0..WRITES {
            fds[(first + i) % FDS].write(1).unwrap();
            if i % 64 == 0 {
                // Lets the reader empty them all and sleep.
                thread::sleep(Duration::from_micros(1));
            }
        }
    };
    thread::scope(|s| {
        for t in 0..THREADS {
            s.spawn(move || write(t));
        }
        let mut read = 0;
        while read < (THREADS * WRITES) as u64 {
            let events = wait(&epoll, LONG);
            assert!(!events.is_empty(), "asleep after {read}");
            for (n, _) in events {
                read += fds[n as usize].read().unwrap();
            }
        }
    });
    assert_eq!(wait(&epoll, 0), []);
}

/// As a worker is told of what a channel has: the message is there once the
/// eventfd says so.
#[test]
fn an_eventfd_orders_what_it_signals() {
    const MESSAGES: u64 = 100_000;
    let (epoll, e) = (Epoll::new().unwrap(), eventfd());
    add(&epoll, &e, EventSet::IN, 0).unwrap();
    let (tx, rx) = mpsc::channel();
    let signal = e.try_clone().unwrap();
    let t = thread::spawn(move || {
        for i in 0..MESSAGES {
            tx.send(i).unwrap();
            signal.write(1).unwrap();
        }
    });
    let mut next = 0;
    while next < MESSAGES {
        assert_eq!(wait(&epoll, LONG).len(), 1, "after {next}");
        e.read().unwrap();
        for i in rx.try_iter() {
            assert_eq!(i, next);
            next += 1;
        }
    }
    t.join().unwrap();
}

/// Several threads read one eventfd as others write it: each unit is read
/// once.
#[test]
fn a_counter_is_exact_among_threads() {
    const WRITERS: u64 = 4;
    const WRITES: u64 = 50_000;
    let e = eventfd();
    let total = AtomicU64::new(0);
    thread::scope(|s| {
        for _ in 0..WRITERS {
            s.spawn(|| {
                for _ in 0..WRITES {
                    e.write(1).unwrap();
                }
            });
            s.spawn(|| {
                while total.load(Ordering::Acquire) < WRITERS * WRITES {
                    if let Ok(n) = e.read() {
                        total.fetch_add(n, Ordering::AcqRel);
                    }
                }
            });
        }
    });
    assert_eq!(total.load(Ordering::Acquire), WRITERS * WRITES);
    assert!(!readable(&e));
}
