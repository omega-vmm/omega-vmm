//! A vhost-user backend to test against, which may misbehave.
//!
//! Its device is virtio-rng's: each request's writable buffers are filled.

use super::backend::{F_PROTOCOL_FEATURES, PROTOCOL_F_MQ, PROTOCOL_F_REPLY_ACK, Request};
use crate::device::COMMON_FEATURES;
use crate::readable;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use virtio_bindings::virtio_config::VIRTIO_F_ACCESS_PLATFORM;
use virtio_queue::{Queue, QueueT};
use virtio_spec::features::bit;
use vm_memory::{Bytes, FileOffset, GuestAddress, GuestMemoryMmap};
use vmm_sys_util::sock_ctrl_msg::ScmSocket;

/// What it writes to each writable byte.
pub(crate) const FILL: u8 = 0x5a;
const NEED_REPLY: u32 = 1 << 3;

/// What it does with a request instead of what it should.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Odd {
    /// Nothing, and answers no more.
    Silence,
    HangUp,
    /// Says that it failed.
    Refuse,
    /// Sends this.
    Reply(&'static [u32]),
    /// Answers a byte at a time, each just before patience might end.
    Trickle,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Script {
    pub(crate) features: u64,
    pub(crate) protocol: u64,
    pub(crate) queues: u64,
    pub(crate) odd: Option<(Request, Odd)>,
}

/// One that behaves, and offers all that the VMM's own devices do.
pub(crate) const GOOD: Script = Script {
    features: COMMON_FEATURES & !bit(VIRTIO_F_ACCESS_PLATFORM) | F_PROTOCOL_FEATURES,
    protocol: PROTOCOL_F_MQ | PROTOCOL_F_REPLY_ACK,
    queues: 2,
    odd: None,
};

#[derive(Debug, Default)]
pub(crate) struct State {
    /// The connection, for a test to end.
    socket: Option<UnixStream>,
    pub(crate) requests: Vec<Request>,
    /// Those that `SET_FEATURES` gave.
    pub(crate) features: u64,
    /// What `SET_PROTOCOL_FEATURES` gave.
    protocol: u64,
    /// Guest RAM, and what to take from an address in the VMM for one of the
    /// guest's.
    ram: Option<(GuestMemoryMmap, u64)>,
    rings: BTreeMap<u32, Ring>,
    /// Has it use chains and not signal, as if it were yet to.
    pub(crate) mute: bool,
}

#[derive(Debug, Default)]
struct Ring {
    size: u16,
    base: u16,
    /// Of the descriptors, the used and the available ring, in the VMM.
    at: [u64; 3],
    call: Option<File>,
    kick: Option<File>,
    enabled: bool,
    /// While it runs.
    queue: Option<Queue>,
}

/// The backend, which lives until its frontend hangs up.
#[derive(Clone, Debug)]
pub(crate) struct Mock {
    pub(crate) path: PathBuf,
    pub(crate) state: Arc<Mutex<State>>,
}

impl Mock {
    pub(crate) fn new(script: Script) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("vhost-user-{}-{n}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let listener = UnixListener::bind(&path).unwrap();
        let state = Arc::<Mutex<State>>::default();
        let mock = Self {
            path: path.clone(),
            state: Arc::clone(&state),
        };
        thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            std::fs::remove_file(path).unwrap();
            state.lock().unwrap().socket = Some(socket.try_clone().unwrap());
            serve(&socket, script, &state);
            // As the end of its process would.
            drop(socket.shutdown(Shutdown::Both));
        });
        mock
    }

    /// Waits until it has done what it has been notified of.
    pub(crate) fn settle(&self) {
        loop {
            let state = self.state.lock().unwrap();
            let busy = |r: &Ring| r.runs() && r.kick.as_ref().is_some_and(readable);
            if !state.rings.values().any(busy) {
                return;
            }
            drop(state);
            thread::sleep(Duration::from_micros(20));
        }
    }

    /// Hangs up, as when it is killed.
    pub(crate) fn kill(&self) {
        let state = self.state.lock().unwrap();
        let socket = state.socket.as_ref().unwrap();
        socket.shutdown(Shutdown::Both).unwrap();
    }

    /// Sends `words` that nothing asked for.
    pub(crate) fn say(&self, words: &[u32]) {
        let state = self.state.lock().unwrap();
        send(state.socket.as_ref().unwrap(), words);
    }

    pub(crate) fn running(&self) -> usize {
        let state = self.state.lock().unwrap();
        state.rings.values().filter(|r| r.queue.is_some()).count()
    }
}

impl Ring {
    const fn runs(&self) -> bool {
        self.enabled && self.queue.is_some()
    }

    /// Uses every chain, and signals if the driver wants it to.
    fn process(&mut self, ram: &GuestMemoryMmap, mute: bool) {
        let Some(queue) = &mut self.queue else { return };
        self.kick.as_ref().unwrap().read_exact(&mut [0; 8]).unwrap();
        let mut used = false;
        loop {
            queue.disable_notification(ram).unwrap();
            while let Some(chain) = queue.pop_descriptor_chain(ram) {
                let head = chain.head_index();
                let mut len = 0;
                for desc in chain.writable() {
                    let fill = vec![FILL; desc.len() as usize];
                    ram.write_slice(&fill, desc.addr()).unwrap();
                    len += desc.len();
                }
                queue.add_used(ram, head, len).unwrap();
                used = true;
            }
            if !queue.enable_notification(ram).unwrap() {
                break;
            }
        }
        // virtio-queue does not look at the driver's flags.
        let flags: u16 = ram
            .load(GuestAddress(queue.avail_ring()), Ordering::Acquire)
            .unwrap();
        let quiet = !queue.event_idx_enabled() && flags & 1 != 0;
        if used && !mute && !quiet && queue.needs_notification(ram).unwrap() {
            let mut call = self.call.as_ref().unwrap();
            call.write_all(&1_u64.to_ne_bytes()).unwrap();
        }
    }
}

fn send(mut socket: &UnixStream, words: &[u32]) {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_ne_bytes()).collect();
    // The frontend may be gone.
    drop(socket.write_all(&bytes));
}

fn serve(socket: &UnixStream, script: Script, state: &Mutex<State>) {
    loop {
        let mut polled = vec![(socket.as_raw_fd(), None)];
        for (&i, r) in &state.lock().unwrap().rings {
            if r.runs() {
                polled.push((r.kick.as_ref().unwrap().as_raw_fd(), Some(i)));
            }
        }
        let mut fds: Vec<_> = (polled.iter())
            .map(|&(fd, _)| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        // SAFETY: poll reads and writes the pollfds of the vector.
        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        let mut state = state.lock().unwrap();
        for (fd, (_, ring)) in fds.iter().zip(polled) {
            if fd.revents == 0 {
                continue;
            }
            let Some(i) = ring else {
                if !state.message(socket, script) {
                    return;
                }
                // Which may have stopped the rings.
                break;
            };
            let State {
                ram, rings, mute, ..
            } = &mut *state;
            let (ram, _) = ram.as_ref().unwrap();
            rings.get_mut(&i).unwrap().process(ram, *mute);
        }
    }
}

impl State {
    /// Does what the next message asks; false if there is to be no other.
    fn message(&mut self, mut socket: &UnixStream, script: Script) -> bool {
        let mut header = [0; 12];
        let Ok((12, file)) = socket.recv_with_fd(&mut header) else {
            return false;
        };
        let word = |b: &[u8]| u32::from_ne_bytes(b.try_into().unwrap());
        let long = |b: &[u8]| u64::from_ne_bytes(b.try_into().unwrap());
        let (number, flags) = (word(&header[..4]), word(&header[4..8]));
        let mut payload = vec![0; word(&header[8..]) as usize];
        socket.read_exact(&mut payload).unwrap();
        let request = REQUESTS.into_iter().find(|&r| r as u32 == number);
        let request = request.expect("a request it knows");
        self.requests.push(request);

        let number_of = |payload: &[u8]| long(&payload[..8]);
        let mut value = None;
        match request {
            Request::GetFeatures => value = Some(script.features),
            Request::GetProtocolFeatures => value = Some(script.protocol),
            Request::GetQueueNum => value = Some(script.queues),
            Request::SetFeatures => {
                self.features = number_of(&payload);
                let unknown = self.features & !script.features;
                assert_eq!(unknown, 0, "features it did not offer");
            }
            Request::SetProtocolFeatures => self.protocol = number_of(&payload),
            Request::SetOwner => {}
            Request::SetMemTable => {
                assert_eq!(word(&payload[..4]), 1, "one region");
                let [gpa, len, here, offset] = [8, 16, 24, 32].map(|at| long(&payload[at..at + 8]));
                let file = FileOffset::new(file.unwrap(), offset);
                let region = (GuestAddress(gpa), len as usize, Some(file));
                let ram = GuestMemoryMmap::from_ranges_with_files([region]).unwrap();
                self.ram = Some((ram, here.wrapping_sub(gpa)));
            }
            Request::SetVringCall | Request::SetVringKick => {
                let index = number_of(&payload) as u32;
                let ring = self.rings.entry(index).or_default();
                if request == Request::SetVringCall {
                    ring.call = file;
                } else {
                    ring.kick = file;
                    self.start(index);
                }
            }
            Request::SetVringNum => self.ring(&payload).size = word(&payload[4..]) as u16,
            Request::SetVringBase => self.ring(&payload).base = word(&payload[4..]) as u16,
            Request::SetVringEnable => self.ring(&payload).enabled = word(&payload[4..]) == 1,
            Request::SetVringAddr => {
                self.ring(&payload).at = [8, 16, 24].map(|at| long(&payload[at..at + 8]));
            }
            Request::GetVringBase => {
                let ring = self.ring(&payload);
                let queue = ring.queue.take().expect("a queue that runs");
                (ring.call, ring.kick) = (None, None);
                let state = [word(&payload[..4]), queue.next_avail().into()];
                value = Some(long(state.map(u32::to_ne_bytes).as_flattened()));
            }
        }

        let acks = self.protocol & PROTOCOL_F_REPLY_ACK != 0 && flags & NEED_REPLY != 0;
        let mut value = value.or_else(|| acks.then_some(0));
        let mut pause = Duration::ZERO;
        match script.odd.filter(|&(at, _)| at == request) {
            None => {}
            Some((_, Odd::Silence)) => value = None,
            Some((_, Odd::HangUp)) => return false,
            Some((_, Odd::Refuse)) => value = Some(1),
            Some((_, Odd::Reply(words))) => {
                send(socket, words);
                return true;
            }
            Some((_, Odd::Trickle)) => pause = Duration::from_secs(1),
        }
        if let Some(value) = value {
            let words = [number, 1 | 1 << 2, 8].map(u32::to_ne_bytes);
            let reply = [words.as_flattened(), &value.to_ne_bytes()].concat();
            if pause.is_zero() {
                drop(socket.write_all(&reply));
            }
            for byte in reply.iter().filter(|_| !pause.is_zero()) {
                if socket.write_all(&[*byte]).is_err() {
                    return false;
                }
                thread::sleep(pause);
            }
        }
        true
    }

    /// The ring whose index `payload` starts with.
    fn ring(&mut self, payload: &[u8]) -> &mut Ring {
        let index = u32::from_ne_bytes(payload[..4].try_into().unwrap());
        self.rings.entry(index).or_default()
    }

    /// Has ring `index` go on from its base.
    fn start(&mut self, index: u32) {
        let (ram, offset) = self.ram.as_ref().expect("memory before a ring");
        let ring = self.rings.get_mut(&index).unwrap();
        assert!(ring.call.is_some(), "a call before a kick");
        let mut queue = Queue::new(ring.size).unwrap();
        let [desc, used, avail] = ring.at.map(|at| GuestAddress(at.wrapping_sub(*offset)));
        queue.set_size(ring.size);
        queue.try_set_desc_table_address(desc).unwrap();
        queue.try_set_used_ring_address(used).unwrap();
        queue.try_set_avail_ring_address(avail).unwrap();
        queue.set_event_idx(self.features & 1 << 29 != 0);
        queue.set_next_avail(ring.base);
        queue.set_next_used(queue.used_idx(ram, Ordering::Acquire).unwrap().0);
        queue.set_ready(true);
        ring.queue = Some(queue);
    }
}

const REQUESTS: [Request; 14] = [
    Request::GetFeatures,
    Request::SetFeatures,
    Request::SetOwner,
    Request::SetMemTable,
    Request::SetVringNum,
    Request::SetVringAddr,
    Request::SetVringBase,
    Request::GetVringBase,
    Request::SetVringKick,
    Request::SetVringCall,
    Request::GetProtocolFeatures,
    Request::SetProtocolFeatures,
    Request::GetQueueNum,
    Request::SetVringEnable,
];

/// Shared RAM of one region at `at`, over the file behind `of`.
pub(crate) fn alias(of: &GuestMemoryMmap, at: u64) -> GuestMemoryMmap {
    use vm_memory::{GuestMemoryBackend, GuestMemoryRegion};
    let region = of.iter().next().unwrap();
    let file = region.file_offset().unwrap().clone();
    GuestMemoryMmap::from_ranges_with_files([(GuestAddress(at), region.len() as usize, Some(file))])
        .unwrap()
}
